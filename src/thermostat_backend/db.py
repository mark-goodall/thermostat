import sqlite3
import threading
from datetime import datetime
from pathlib import Path

from thermostat_backend.migrate import LATEST_VERSION, schema_version

# The current schema, for new databases. Existing ones are brought up to date with
# `thermostat-migrate` (see migrate.py); keep the two in step.
SCHEMA = """
CREATE TABLE IF NOT EXISTS readings (
    id              INTEGER PRIMARY KEY,
    time            TEXT    NOT NULL,  -- board's local time, ISO 8601 with offset
    output_disabled INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS zone_readings (
    reading_id  INTEGER NOT NULL REFERENCES readings(id),
    time        TEXT    NOT NULL,  -- same as readings.time
    name        TEXT    NOT NULL,
    temperature REAL    NOT NULL,
    setpoint    REAL    NOT NULL,
    output      INTEGER NOT NULL,
    humidity    REAL,              -- % RH; NULL if the sensor doesn't report it (schema version 1)
    PRIMARY KEY (reading_id, name)
);
CREATE INDEX IF NOT EXISTS readings_time ON readings(time);
CREATE INDEX IF NOT EXISTS zone_readings_time ON zone_readings(time);
CREATE TABLE IF NOT EXISTS power_down (
    id         INTEGER PRIMARY KEY,
    start_time TEXT NOT NULL,  -- ISO 8601 with offset
    end_time   TEXT NOT NULL   -- ISO 8601 with offset
);
CREATE INDEX IF NOT EXISTS power_down_start_time ON power_down(start_time);
"""


class SchemaVersionError(RuntimeError):
    pass


class Database:
    def __init__(self, path: Path) -> None:
        # FastAPI runs sync endpoints in a thread pool, so share one connection behind a lock.
        self._conn = sqlite3.connect(path, check_same_thread=False)
        self._conn.execute("PRAGMA foreign_keys = ON")
        self._conn.execute("PRAGMA journal_mode = WAL")
        version = schema_version(self._conn)
        if version is None:  # new, empty database
            with self._conn:
                self._conn.executescript(SCHEMA)
                self._conn.execute(f"PRAGMA user_version = {LATEST_VERSION}")
        elif version < LATEST_VERSION:
            raise SchemaVersionError(
                f"{path} has schema version {version}, this server needs {LATEST_VERSION}: "
                f"run `thermostat-migrate {path}` first"
            )
        elif version > LATEST_VERSION:
            raise SchemaVersionError(f"{path} has schema version {version}, newer than this server's {LATEST_VERSION}")
        self._lock = threading.Lock()

    def record(
        self,
        time: datetime,
        output_disabled: bool,
        zones: list[tuple[str, float, float, float | None, bool]],
    ) -> int:
        """Store one publish; zones are (name, temperature, setpoint, humidity, output)."""
        time_text = time.isoformat()
        with self._lock, self._conn:
            cur = self._conn.execute(
                "INSERT INTO readings (time, output_disabled) VALUES (?, ?)",
                (time_text, output_disabled),
            )
            reading_id = cur.lastrowid
            self._conn.executemany(
                "INSERT INTO zone_readings (reading_id, time, name, temperature, setpoint, humidity, output)"
                " VALUES (?, ?, ?, ?, ?, ?, ?)",
                [(reading_id, time_text, *zone) for zone in zones],
            )
        assert reading_id is not None  # always set after a successful INSERT
        return reading_id

    def zone_readings_since(self, since: datetime) -> list[tuple[str, str, float, float, bool, bool, float | None]]:
        """(time, name, temperature, setpoint, output, output_disabled, humidity) for readings after `since`,
        oldest first. output_disabled is the board's, from the publish the zone reading came in."""
        with self._lock:
            rows = self._conn.execute(
                "SELECT z.time, z.name, z.temperature, z.setpoint, z.output, r.output_disabled, z.humidity"
                " FROM zone_readings z JOIN readings r ON r.id = z.reading_id"
                " WHERE unixepoch(z.time) > unixepoch(?) ORDER BY unixepoch(z.time), z.name",
                (since.isoformat(),),
            ).fetchall()
        return [
            (time, name, temperature, setpoint, bool(output), bool(disabled), humidity)
            for time, name, temperature, setpoint, output, disabled, humidity in rows
        ]

    def power_downs_between(self, after: datetime, before: datetime, limit: int) -> list[tuple[str, str]]:
        """The first `limit` power-downs not ended by `after` and starting before `before` (so
        including any in progress at `after`), as stored, earliest first."""
        # Compare as epoch seconds: stored offsets can differ, so text order is not time order.
        with self._lock:
            return self._conn.execute(
                "SELECT start_time, end_time FROM power_down"
                " WHERE unixepoch(end_time) > unixepoch(?) AND unixepoch(start_time) < unixepoch(?)"
                " ORDER BY unixepoch(start_time) LIMIT ?",
                (after.isoformat(), before.isoformat(), limit),
            ).fetchall()

    def power_downs(self) -> list[tuple[int, str, str]]:
        """All power-downs as (id, start_time, end_time), earliest first."""
        with self._lock:
            return self._conn.execute(
                "SELECT id, start_time, end_time FROM power_down ORDER BY unixepoch(start_time)"
            ).fetchall()

    def add_power_down(self, start: datetime, end: datetime) -> int:
        with self._lock, self._conn:
            power_down_id = self._conn.execute(
                "INSERT INTO power_down (start_time, end_time) VALUES (?, ?)",
                (start.isoformat(timespec="seconds"), end.isoformat(timespec="seconds")),
            ).lastrowid
        assert power_down_id is not None  # always set after a successful INSERT
        return power_down_id

    def delete_power_down(self, power_down_id: int) -> None:
        with self._lock, self._conn:
            self._conn.execute("DELETE FROM power_down WHERE id = ?", (power_down_id,))

    def prune_power_downs(self, now: datetime) -> int:
        """Delete power-downs with end_time < now; returns how many were deleted."""
        with self._lock, self._conn:
            return self._conn.execute(
                "DELETE FROM power_down WHERE unixepoch(end_time) < unixepoch(?)", (now.isoformat(),)
            ).rowcount
