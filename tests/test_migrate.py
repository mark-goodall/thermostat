import sqlite3
import sys
from datetime import UTC, datetime

import pytest

from thermostat_backend import migrate
from thermostat_backend.db import Database, SchemaVersionError

# The schema before versioning (commit 932cde4), as every existing database has it.
SCHEMA_V0 = """
CREATE TABLE IF NOT EXISTS readings (
    id              INTEGER PRIMARY KEY,
    time            TEXT    NOT NULL,
    output_disabled INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS zone_readings (
    reading_id  INTEGER NOT NULL REFERENCES readings(id),
    time        TEXT    NOT NULL,
    name        TEXT    NOT NULL,
    temperature REAL    NOT NULL,
    setpoint    REAL    NOT NULL,
    output      INTEGER NOT NULL,
    PRIMARY KEY (reading_id, name)
);
CREATE INDEX IF NOT EXISTS readings_time ON readings(time);
CREATE INDEX IF NOT EXISTS zone_readings_time ON zone_readings(time);
CREATE TABLE IF NOT EXISTS power_down (
    id         INTEGER PRIMARY KEY,
    start_time TEXT NOT NULL,
    end_time   TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS power_down_start_time ON power_down(start_time);
"""


@pytest.fixture
def old_db(tmp_path):
    """A version-0 database with a reading and a power-down in it, in WAL mode like the server's."""
    path = tmp_path / "thermostat.db"
    conn = sqlite3.connect(path)
    conn.execute("PRAGMA journal_mode = WAL")
    conn.executescript(SCHEMA_V0)
    conn.execute("INSERT INTO readings (time, output_disabled) VALUES ('2026-12-02T10:00:00+00:00', 0)")
    conn.execute("INSERT INTO zone_readings VALUES (1, '2026-12-02T10:00:00+00:00', 'Upstairs', 17.8, 20.0, 1)")
    conn.execute(
        "INSERT INTO power_down (start_time, end_time)"
        " VALUES ('2026-12-03T09:00:00+00:00', '2026-12-03T13:00:00+00:00')"
    )
    conn.commit()
    conn.close()
    return path


def columns(path, table="zone_readings"):
    return [tuple(row[1:]) for row in sqlite3.connect(path).execute(f"PRAGMA table_info({table})")]


def run_main(monkeypatch, *args):
    monkeypatch.setattr(sys, "argv", ["thermostat-migrate", *map(str, args)])
    migrate.main()


def test_server_refuses_an_old_database(old_db):
    with pytest.raises(SchemaVersionError, match="thermostat-migrate"):
        Database(old_db)


def test_migrate_adds_humidity_and_keeps_data(old_db, monkeypatch, capsys):
    run_main(monkeypatch, old_db)
    out = capsys.readouterr().out
    assert "applied 0 -> 1: add zone_readings.humidity" in out and "now at schema version 1" in out

    conn = sqlite3.connect(old_db)
    assert conn.execute("PRAGMA user_version").fetchone() == (1,)
    assert conn.execute("SELECT name, temperature, setpoint, output, humidity FROM zone_readings").fetchall() == [
        ("Upstairs", 17.8, 20.0, 1, None)
    ]
    assert conn.execute("SELECT count(*) FROM power_down").fetchone() == (1,)

    # The server now opens it and stores humidity.
    db = Database(old_db)
    db.record(datetime(2026, 12, 2, 10, 1, tzinfo=UTC), False, [("Upstairs", 17.9, 20.0, 60.0, True)])
    assert sqlite3.connect(old_db).execute("SELECT humidity FROM zone_readings ORDER BY reading_id").fetchall() == [
        (None,),
        (60.0,),
    ]


def test_migrated_and_new_databases_have_the_same_tables(old_db, tmp_path, monkeypatch):
    run_main(monkeypatch, old_db, "--no-backup")
    new = tmp_path / "new.db"
    Database(new)
    for table in ("readings", "zone_readings", "power_down"):
        assert columns(old_db, table) == columns(new, table)
    assert sqlite3.connect(new).execute("PRAGMA user_version").fetchone() == (migrate.LATEST_VERSION,)


def test_migrate_backs_up_first_and_is_a_no_op_when_current(old_db, monkeypatch, capsys):
    run_main(monkeypatch, old_db)
    backups = list(old_db.parent.glob("thermostat.db.bak-*"))
    assert len(backups) == 1
    # The backup is the untouched version-0 database, data included.
    conn = sqlite3.connect(backups[0])
    assert conn.execute("PRAGMA user_version").fetchone() == (0,)
    assert conn.execute("SELECT count(*) FROM zone_readings").fetchone() == (1,)
    assert "humidity" not in [c[0] for c in columns(backups[0])]

    capsys.readouterr()
    run_main(monkeypatch, old_db)
    assert "already at schema version 1; nothing to do" in capsys.readouterr().out
    assert len(list(old_db.parent.glob("thermostat.db.bak-*"))) == 1  # no second backup


def test_failed_migration_leaves_the_database_unchanged(old_db, monkeypatch):
    monkeypatch.setattr(
        migrate,
        "MIGRATIONS",
        [*migrate.MIGRATIONS, (2, "broken", "ALTER TABLE no_such_table ADD COLUMN x")],
    )
    monkeypatch.setattr(migrate, "LATEST_VERSION", 2)
    conn = sqlite3.connect(old_db, isolation_level=None)
    with pytest.raises(sqlite3.OperationalError):
        migrate.migrate(conn)
    # Step 1 committed on its own; step 2 rolled back, so the version stays at 1.
    assert conn.execute("PRAGMA user_version").fetchone() == (1,)
    assert "humidity" in [c[0] for c in columns(old_db)]


def test_server_refuses_a_newer_database(tmp_path):
    path = tmp_path / "future.db"
    Database(path)
    sqlite3.connect(path).execute(f"PRAGMA user_version = {migrate.LATEST_VERSION + 1}")
    with pytest.raises(SchemaVersionError, match="newer"):
        Database(path)


def test_new_database_is_created_at_the_latest_version(tmp_path):
    path = tmp_path / "fresh.db"
    Database(path)
    Database(path)  # reopening is fine
    assert sqlite3.connect(path).execute("PRAGMA user_version").fetchone() == (migrate.LATEST_VERSION,)
    with pytest.raises(ValueError, match="empty"):
        migrate.migrate(sqlite3.connect(tmp_path / "empty.db", isolation_level=None))
